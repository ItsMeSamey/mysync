use super::*;
use crate::address::{AddressBackend, AddressSpec, CreateAddress, Readback};
use crate::packet::{PacketRing, receive_ring, send_ring};
use crate::route::{
    CreateDefault, DefaultRouteConsent, DefaultRouteError, EffectiveIpv4Default,
    Ipv4DefaultRetirement, Ipv4DefaultRow, Ipv4DefaultSpec, Ipv4InterfaceMetric, RouteBackend,
};
use centeral_sdk::vpn::{ClientConfiguration, ClientDnsPolicy, ExitDestinationPolicy, ExitNetwork};
use std::{
    cell::{Cell, RefCell, UnsafeCell},
    ptr::NonNull,
    rc::Rc,
    time::Duration,
};

const ORIGINAL: u64 = 41;

#[derive(Clone)]
struct Mock(Rc<Facts>);

struct Facts {
    creates: Cell<usize>,
    closes: Cell<usize>,
    current_luid: Cell<Option<AdapterIdentity>>,
    present: Cell<Option<bool>>,
    distinct_interface: Cell<Option<AdapterIdentity>>,
    create_failure: Cell<Option<CreateFailure>>,
    starts: Cell<usize>,
    ends: Cell<usize>,
    end_panics: Cell<bool>,
    wait_budget: Cell<Duration>,
    ring: RingMock,
    address: RefCell<AddressMock>,
    route: RefCell<RouteMock>,
}

impl Mock {
    fn new() -> Self {
        Self(Rc::new(Facts {
            creates: Cell::new(0),
            closes: Cell::new(0),
            current_luid: Cell::new(Some(id(ORIGINAL))),
            present: Cell::new(Some(true)),
            distinct_interface: Cell::new(None),
            create_failure: Cell::new(None),
            starts: Cell::new(0),
            ends: Cell::new(0),
            end_panics: Cell::new(false),
            wait_budget: Cell::new(Duration::ZERO),
            ring: RingMock::default(),
            address: RefCell::default(),
            route: RefCell::default(),
        }))
    }
}

impl Backend for Mock {
    type Handle = u64;
    type Session = usize;
    fn start_session(&self, adapter: &u64, capacity: u32) -> std::io::Result<usize> {
        assert_eq!(*adapter, ORIGINAL);
        assert_eq!(capacity, 256 * 1024);
        let id = self.0.starts.get() + 1;
        self.0.starts.set(id);
        Ok(id)
    }
    fn end_session(&self, id: usize) {
        assert_eq!(id, self.0.starts.get());
        self.0.ends.set(self.0.ends.get() + 1);
        assert!(!self.0.end_panics.get(), "model uncertain EndSession");
    }
    fn receive_packet(&self, id: &usize, output: &mut [u8]) -> std::io::Result<PacketReceive> {
        assert_eq!(*id, self.0.starts.get());
        receive_ring(&self.0.ring, output)
    }
    fn send_packet(&self, id: &usize, bytes: &[u8]) -> std::io::Result<PacketSend> {
        assert_eq!(*id, self.0.starts.get());
        send_ring(&self.0.ring, bytes)
    }
    fn wait_readable(&self, id: &usize, timeout: Duration) -> std::io::Result<PacketReadiness> {
        assert_eq!(*id, self.0.starts.get());
        self.0.wait_budget.set(timeout);
        Ok(PacketReadiness::Timeout)
    }
    fn create(&self) -> Result<u64, CreateFailure> {
        self.0.creates.set(self.0.creates.get() + 1);
        self.0.create_failure.get().map_or(Ok(ORIGINAL), Err)
    }
    fn identity(&self, handle: &u64) -> Option<AdapterIdentity> {
        assert_eq!(*handle, ORIGINAL);
        self.0.current_luid.get()
    }
    fn all_interfaces_absent(&self, observed: &[Option<AdapterIdentity>]) -> bool {
        self.0.present.get() == Some(false)
            && self.0.distinct_interface.get().is_none_or(|present| {
                !observed
                    .iter()
                    .flatten()
                    .any(|item| item.luid == present.luid || item.guid == present.guid)
            })
    }
    fn close(&self, handle: u64) {
        assert_eq!(handle, ORIGINAL);
        self.0.closes.set(self.0.closes.get() + 1);
    }
}

fn id(luid: u64) -> AdapterIdentity {
    let mut guid = [0; 16];
    guid[8..].copy_from_slice(&luid.to_be_bytes());
    AdapterIdentity {
        luid: NonZeroU64::new(luid).unwrap(),
        guid,
    }
}

fn binding() -> LeaseBinding {
    LeaseBinding {
        provider_instance_id: "provider".into(),
        provider_generation: 2,
        account_id: "account".into(),
        session_id: "session".into(),
        owner_app_id: "app".into(),
        peer_account_id: "peer".into(),
        peer_id: "device".into(),
        operation_id: centeral_sdk::protocol::SessionOperationId {
            namespace: "0123456789abcdef0123456789abcdef".into(),
            sequence: 7,
        },
        lease_id: "lease".into(),
        underlay_epoch: 8,
        config_digest: "ab".repeat(32),
    }
}

fn fixture() -> (LeaseBinding, ProvisioningConsent, Mock, Slot<Mock>) {
    let binding = binding();
    let consent = ProvisioningConsent::from_confirmed_local_provisioning(
        binding.clone(),
        Instant::now() + Duration::from_secs(30),
    )
    .unwrap();
    let backend = Mock::new();
    let owner = Slot::new(binding.clone(), backend.clone());
    (binding, consent, backend, owner)
}

#[test]
fn lost_dns_set_reply_before_address_create_requires_original_absence() {
    use crate::dns_registration::{RegistrationIo, RegistrationReadback};

    struct LostSet;
    impl RegistrationIo for LostSet {
        fn identity(&self) -> Option<AdapterIdentity> {
            Some(id(ORIGINAL))
        }
        fn read_registration(&self, _: AdapterIdentity) -> io::Result<RegistrationReadback> {
            Ok(RegistrationReadback::Enabled)
        }
        fn suppress_registration(&self, _: AdapterIdentity) -> io::Result<()> {
            Err(io::ErrorKind::TimedOut.into())
        }
    }

    let (binding, configuration, consent, mock, mut owner, adapter) = address_fixture(false);
    assert!(
        owner
            .dns_registration
            .prepare(&LostSet, adapter, &|| true)
            .is_err()
    );
    assert!(matches!(
        owner.prepare_addresses(&binding, &configuration, &consent, || true),
        Err(AddressError::RetireOriginal)
    ));
    assert!(mock.0.address.borrow().rows[0].is_none());
    assert!(matches!(
        owner.retire_adapter_setup(&binding),
        SetupRetirement::Pending
    ));
    assert_eq!(mock.0.closes.get(), 0);
    assert!(matches!(
        owner.retire_source_preparation(&binding),
        SourcePreparationRetirement::Pending
    ));
    assert_eq!(mock.0.closes.get(), 1);
    mock.0.present.set(Some(false));
    for _ in 0..2 {
        let SourcePreparationRetirement::Verified(proof) =
            owner.retire_source_preparation(&binding)
        else {
            panic!("every exact retry must report the same positively observed absence");
        };
        assert_eq!(proof.binding(), &binding);
        assert_eq!(proof.adapter(), adapter);
        assert!(matches!(
            owner.retire_adapter_setup(&binding),
            SetupRetirement::Pending
        ));
        assert_eq!(mock.0.closes.get(), 1);
    }
    let mut foreign = binding.clone();
    foreign.underlay_epoch += 1;
    assert!(matches!(
        owner.retire_source_preparation(&foreign),
        SourcePreparationRetirement::ForeignBinding
    ));
}

#[test]
fn foreign_or_revoked_approval_cannot_create() {
    let (binding, consent, mock, mut owner) = fixture();
    let mut foreign = binding.clone();
    foreign.underlay_epoch += 1;
    assert_eq!(
        owner.provision(&foreign, &consent, || true),
        Err(ProvisionError::ForeignBinding)
    );
    assert_eq!(
        owner.provision(&binding, &consent, || false),
        Err(ProvisionError::ApprovalExpiredOrRevoked)
    );
    assert!(
        ProvisioningConsent::from_confirmed_local_provisioning(binding, Instant::now()).is_none()
    );
    assert_eq!(mock.0.creates.get(), 0);
}

#[test]
fn exact_retry_uses_the_existing_original_handle_and_detects_identity_change() {
    let (binding, consent, mock, mut owner) = fixture();
    for _ in 0..2 {
        assert_eq!(
            owner.provision(&binding, &consent, || true),
            Ok(id(ORIGINAL))
        );
    }
    mock.0.current_luid.set(Some(id(42)));
    assert_eq!(
        owner.provision(&binding, &consent, || true),
        Err(ProvisionError::CleanupPending)
    );
    assert_eq!(mock.0.creates.get(), 1);
}

#[test]
fn reference_clearance_and_original_absence_are_required_for_closed() {
    let (binding, consent, mock, mut owner) = fixture();
    assert_eq!(
        owner.provision(&binding, &consent, || true),
        Ok(id(ORIGINAL))
    );
    let mut foreign = binding.clone();
    foreign.session_id = "foreign".into();
    assert_eq!(
        owner.release(&RoutesCleared::from_confirmed_cleanup(
            foreign,
            Some(id(ORIGINAL))
        )),
        ReleaseState::ForeignBinding
    );
    assert_eq!(
        owner.release(&RoutesCleared::from_confirmed_cleanup(
            binding.clone(),
            None
        )),
        ReleaseState::ReferencesNotCleared
    );
    assert_eq!(
        owner.release(&RoutesCleared::from_confirmed_cleanup(
            binding.clone(),
            Some(id(42))
        )),
        ReleaseState::ReferencesNotCleared
    );
    assert_eq!(mock.0.closes.get(), 0);
    let proof = RoutesCleared::from_confirmed_cleanup(binding.clone(), Some(id(ORIGINAL)));
    assert_eq!(owner.release(&proof), ReleaseState::CleanupPending);
    mock.0.present.set(None);
    assert_eq!(owner.release(&proof), ReleaseState::CleanupPending);
    mock.0.present.set(Some(false));
    assert_eq!(owner.release(&proof), ReleaseState::Closed);
    assert_eq!(owner.release(&proof), ReleaseState::Closed);
    assert_eq!(
        owner.provision(&binding, &consent, || true),
        Err(ProvisionError::OperationFinished)
    );
    assert_eq!(mock.0.closes.get(), 1);
    assert_eq!(mock.0.creates.get(), 1);
}

#[test]
fn revocation_during_create_keeps_an_unpublished_original_for_exact_cleanup() {
    let (binding, consent, mock, mut owner) = fixture();
    let current = Cell::new(true);
    assert_eq!(
        owner.provision(&binding, &consent, || current.replace(false)),
        Err(ProvisionError::ApprovalExpiredOrRevoked)
    );
    assert_eq!(mock.0.creates.get(), 1);
    let proof = RoutesCleared::from_confirmed_cleanup(binding, None);
    mock.0.present.set(Some(false));
    assert_eq!(owner.release(&proof), ReleaseState::Closed);
    assert_eq!(mock.0.closes.get(), 1);
}

#[test]
fn unknown_identity_or_unobserved_native_create_failure_stays_debt() {
    let (binding, consent, mock, mut owner) = fixture();
    mock.0.current_luid.set(None);
    assert_eq!(
        owner.provision(&binding, &consent, || true),
        Err(ProvisionError::CleanupPending)
    );
    let proof = RoutesCleared::from_confirmed_cleanup(binding, None);
    assert_eq!(owner.release(&proof), ReleaseState::CleanupPending);
    assert_eq!(owner.release(&proof), ReleaseState::CleanupPending);
    assert_eq!(mock.0.closes.get(), 1);

    let (binding, consent, mock, mut owner) = fixture();
    mock.0
        .create_failure
        .set(Some(CreateFailure::UnknownEffects));
    for _ in 0..2 {
        assert_eq!(
            owner.provision(&binding, &consent, || true),
            Err(ProvisionError::CleanupPending)
        );
    }
    assert_eq!(
        owner.release(&RoutesCleared::from_confirmed_cleanup(binding, None)),
        ReleaseState::CleanupPending
    );
    assert_eq!(mock.0.creates.get(), 1);
    assert_eq!(mock.0.closes.get(), 0);
}

#[test]
fn failure_before_native_create_can_be_retried_with_original_consent() {
    let (binding, consent, mock, mut owner) = fixture();
    mock.0.create_failure.set(Some(CreateFailure::NotStarted));
    assert_eq!(
        owner.provision(&binding, &consent, || true),
        Err(ProvisionError::CreateNotStarted)
    );
    mock.0.create_failure.set(None);
    assert_eq!(
        owner.provision(&binding, &consent, || true),
        Ok(id(ORIGINAL))
    );
}

#[test]
fn stale_cached_luid_absence_cannot_retire_the_live_handles_changed_identity() {
    let (binding, consent, mock, mut owner) = fixture();
    assert_eq!(
        owner.provision(&binding, &consent, || true),
        Ok(id(ORIGINAL))
    );
    let changed = id(42);
    mock.0.current_luid.set(Some(changed));
    // The originally published LUID 41 is already gone, while the exact live
    // handle now reports LUID/GUID 42 and close leaves its IP interface present.
    mock.0.present.set(Some(false));
    mock.0.distinct_interface.set(Some(changed));
    let proof = RoutesCleared::from_confirmed_cleanup(binding, Some(id(ORIGINAL)));
    assert_eq!(owner.release(&proof), ReleaseState::CleanupPending);
    assert_eq!(mock.0.closes.get(), 1);
    // A later GUID match on a new LUID still bars a false Closed receipt.
    mock.0.distinct_interface.set(Some(AdapterIdentity {
        luid: id(43).luid,
        guid: changed.guid,
    }));
    assert_eq!(owner.release(&proof), ReleaseState::CleanupPending);
    mock.0.distinct_interface.set(None);
    assert_eq!(owner.release(&proof), ReleaseState::Closed);
    assert_eq!(mock.0.closes.get(), 1);
}

#[test]
fn missing_preclose_witness_stays_debt_even_when_cached_identity_is_absent() {
    let (binding, consent, mock, mut owner) = fixture();
    assert_eq!(
        owner.provision(&binding, &consent, || true),
        Ok(id(ORIGINAL))
    );
    mock.0.current_luid.set(None);
    mock.0.present.set(Some(false));
    let proof = RoutesCleared::from_confirmed_cleanup(binding, Some(id(ORIGINAL)));
    assert_eq!(owner.release(&proof), ReleaseState::CleanupPending);
    assert_eq!(owner.release(&proof), ReleaseState::CleanupPending);
    assert_eq!(mock.0.closes.get(), 1);
}

#[test]
fn dropped_command_scope_does_not_drop_parked_owner_or_allow_recreation() {
    let (binding, consent, backend, _) = fixture();
    let mut parking = Parking::Empty;
    parking.begin(&binding).unwrap();
    assert!(parking.park(&binding, backend.clone()));
    {
        let command_owner = parking.exact(&binding).unwrap();
        assert_eq!(
            command_owner.provision(&binding, &consent, || true),
            Ok(id(ORIGINAL))
        );
    }
    assert_eq!(parking.retention(&binding), AdapterRetention::Parked);
    assert_eq!(parking.begin(&binding), Err(AdapterRetention::Parked));
    let mut foreign = binding.clone();
    foreign.operation_id.sequence += 1;
    assert!(parking.exact(&foreign).is_none());
    backend.0.present.set(Some(false));
    let proof = RoutesCleared::from_confirmed_cleanup(binding.clone(), Some(id(ORIGINAL)));
    assert_eq!(
        parking.exact(&binding).unwrap().release(&proof),
        ReleaseState::Closed
    );
    assert_eq!(parking.retention(&binding), AdapterRetention::Closed);
    assert_eq!(backend.0.closes.get(), 1);
}

#[test]
fn interrupted_initialization_is_retained_for_the_exact_binding() {
    let binding = binding();
    let mut parking = Parking::<Mock>::Empty;
    assert_eq!(parking.retention(&binding), AdapterRetention::NoOperation);
    parking.begin(&binding).unwrap();
    assert_eq!(parking.retention(&binding), AdapterRetention::Initializing);
    assert_eq!(
        parking.release_original(&RoutesCleared::from_confirmed_cleanup(
            binding.clone(),
            None
        )),
        ReleaseState::CleanupPending
    );
    parking.fail(&binding);
    assert_eq!(
        parking.retention(&binding),
        AdapterRetention::InitializationUncertain
    );
    assert_eq!(
        parking.begin(&binding),
        Err(AdapterRetention::InitializationUncertain)
    );
    assert!(!parking.park(&binding, Mock::new()));
    assert_eq!(
        parking.release_original(&RoutesCleared::from_confirmed_cleanup(binding, None)),
        ReleaseState::CleanupPending
    );
}

#[test]
fn pre_load_shutdown_seals_original_against_delayed_provider_command() {
    let binding = binding();
    let mut parking = Parking::<Mock>::Empty;
    let proof = RoutesCleared::from_confirmed_cleanup(binding.clone(), None);
    assert_eq!(parking.release_original(&proof), ReleaseState::Closed);
    assert_eq!(parking.begin(&binding), Err(AdapterRetention::Closed));
}

struct RingMock {
    input: UnsafeCell<[u8; 64]>,
    output: UnsafeCell<[u8; 64]>,
    next_read: Cell<Option<usize>>,
    full: Cell<bool>,
    reads: Cell<usize>,
    releases: Cell<usize>,
    allocations: Cell<usize>,
    sends: Cell<usize>,
}

impl Default for RingMock {
    fn default() -> Self {
        Self {
            input: UnsafeCell::new([0; 64]),
            output: UnsafeCell::new([0; 64]),
            next_read: Cell::new(None),
            full: Cell::new(false),
            reads: Cell::new(0),
            releases: Cell::new(0),
            allocations: Cell::new(0),
            sends: Cell::new(0),
        }
    }
}

impl RingMock {
    fn queue(&self, packet: &[u8]) {
        assert!(packet.len() <= 64 && self.next_read.get().is_none());
        // SAFETY: tests queue only while there is no outstanding receive grant.
        unsafe { (&mut *self.input.get())[..packet.len()].copy_from_slice(packet) };
        self.next_read.set(Some(packet.len()));
    }
}

// SAFETY: input and output are separate fixed live regions, used sequentially
// in every test. Terminal calls each update their own count without unwinding.
unsafe impl PacketRing for RingMock {
    fn receive(&self) -> std::io::Result<Option<(NonNull<u8>, usize)>> {
        self.reads.set(self.reads.get() + 1);
        Ok(self
            .next_read
            .take()
            .map(|size| (NonNull::new(self.input.get().cast()).unwrap(), size)))
    }
    unsafe fn release(&self, _: NonNull<u8>) {
        self.releases.set(self.releases.get().wrapping_add(1));
    }
    fn allocate(&self, len: u32) -> std::io::Result<Option<NonNull<u8>>> {
        self.allocations.set(self.allocations.get() + 1);
        if len > 64 || self.full.get() {
            return Ok(None);
        }
        Ok(NonNull::new(self.output.get().cast()))
    }
    unsafe fn send(&self, _: NonNull<u8>) {
        self.sends.set(self.sends.get().wrapping_add(1));
    }
}

fn packet_fixture() -> (
    LeaseBinding,
    ClientConfiguration,
    Mock,
    Slot<Mock>,
    AdapterIdentity,
    Instant,
) {
    let configuration = ClientConfiguration {
        network: ExitNetwork {
            mtu: 1280,
            ipv4: "100.64.0.2".parse().unwrap(),
            ipv6: None,
            dns: vec!["1.1.1.1".parse().unwrap()],
            dns_service: None,
        },
        access: ExitDestinationPolicy::InternetOnly,
        expires_at_unix_seconds: std::time::UNIX_EPOCH.elapsed().unwrap().as_secs() + 60,
        dns_policy: ClientDnsPolicy::ExitOnly,
    };
    let mut binding = binding();
    binding.config_digest = configuration.digest().unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let consent =
        ProvisioningConsent::from_confirmed_local_provisioning(binding.clone(), deadline).unwrap();
    let mock = Mock::new();
    let mut slot = Slot::new(binding.clone(), mock.clone());
    let adapter = slot.provision(&binding, &consent, || true).unwrap();
    (binding, configuration, mock, slot, adapter, deadline)
}

fn ipv4_packet(from: [u8; 4], to: [u8; 4]) -> [u8; 28] {
    let mut packet = [0; 28];
    packet[0] = 0x45;
    packet[2..4].copy_from_slice(&28u16.to_be_bytes());
    packet[8] = 64;
    packet[9] = 17;
    packet[12..16].copy_from_slice(&from);
    packet[16..20].copy_from_slice(&to);
    packet[24..26].copy_from_slice(&8u16.to_be_bytes());
    packet
}

#[test]
fn one_receive_per_attempt_and_release_once_on_short_sink_or_policy_rejection() {
    let (_, config, mock, mut slot, adapter, deadline) = packet_fixture();
    let session = slot
        .start_packets(adapter, config, deadline, || true)
        .unwrap();
    let ring = &mock.0.ring;
    let valid = ipv4_packet([100, 64, 0, 2], [1, 1, 1, 1]);
    let invalid = ipv4_packet([100, 64, 0, 3], [1, 1, 1, 1]);
    let mut output = [0; 64];

    assert_eq!(
        slot.receive_packet(&session, &mut output, || true).unwrap(),
        PacketReceive::Empty
    );
    assert_eq!((ring.reads.get(), ring.releases.get()), (1, 0));
    ring.queue(&valid);
    assert_eq!(
        slot.receive_packet(&session, &mut output[..4], || true)
            .unwrap(),
        PacketReceive::Discarded
    );
    assert_eq!((ring.reads.get(), ring.releases.get()), (2, 1));
    ring.queue(&invalid);
    assert_eq!(
        slot.receive_packet(&session, &mut output, || true).unwrap(),
        PacketReceive::Discarded
    );
    assert_eq!((ring.reads.get(), ring.releases.get()), (3, 2));
    assert_eq!(&output[..28], &[0; 28]);
    ring.queue(&valid);
    assert_eq!(
        slot.receive_packet(&session, &mut output, || true).unwrap(),
        PacketReceive::Packet(28)
    );
    assert_eq!((ring.reads.get(), ring.releases.get()), (4, 3));
    assert_eq!(&output[..28], &valid);
}

#[test]
fn packet_policy_and_sticky_stop_are_checked_before_wintun_allocation() {
    let (_, config, mock, mut slot, adapter, deadline) = packet_fixture();
    let session = slot
        .start_packets(adapter, config, deadline, || true)
        .unwrap();
    let ring = &mock.0.ring;
    let valid = ipv4_packet([1, 1, 1, 1], [100, 64, 0, 2]);
    let invalid = ipv4_packet([1, 1, 1, 1], [100, 64, 0, 3]);

    assert!(matches!(
        slot.send_packet(&session, &invalid, || true),
        Err(PacketError::InvalidPacket)
    ));
    assert_eq!((ring.allocations.get(), ring.sends.get()), (0, 0));
    ring.full.set(true);
    assert_eq!(
        slot.send_packet(&session, &valid, || true).unwrap(),
        PacketSend::Full
    );
    assert_eq!((ring.allocations.get(), ring.sends.get()), (1, 0));
    ring.full.set(false);
    assert_eq!(
        slot.send_packet(&session, &valid, || true).unwrap(),
        PacketSend::Sent
    );
    assert_eq!((ring.allocations.get(), ring.sends.get()), (2, 1));
    // SAFETY: send returned, the test is sequential, and the grant is consumed.
    assert_eq!(unsafe { &(&*ring.output.get())[..28] }, &valid);
    session.mark_stopped();
    assert!(matches!(
        slot.send_packet(&session, &valid, || true),
        Err(PacketError::Revoked)
    ));
    assert_eq!((ring.allocations.get(), ring.sends.get()), (2, 1));
}

#[test]
fn session_epoch_stop_and_adapter_release_keep_exact_native_ownership() {
    let (binding, config, mock, mut slot, adapter, deadline) = packet_fixture();
    let mut changed = config.clone();
    changed.expires_at_unix_seconds += 1;
    assert!(matches!(
        slot.start_packets(adapter, changed, deadline, || true),
        Err(PacketError::ConfigMismatch)
    ));
    let old = slot
        .start_packets(adapter, config.clone(), deadline, || true)
        .unwrap();
    assert_eq!(slot.stop_packets(&old), PacketStop::Closed);
    assert_eq!(slot.stop_packets(&old), PacketStop::Closed);
    let live = slot
        .start_packets(adapter, config.clone(), deadline, || true)
        .unwrap();
    assert_eq!(slot.stop_packets(&old), PacketStop::ForeignSession);
    assert!(matches!(
        slot.send_packet(&old, &[1], || true),
        Err(PacketError::ForeignSession)
    ));
    assert_eq!(mock.0.ends.get(), 1);
    assert_eq!(
        slot.wait_readable(&live, Duration::from_secs(1), || true)
            .unwrap(),
        PacketReadiness::Timeout
    );
    assert_eq!(mock.0.wait_budget.get(), MAX_WINTUN_READ_WAIT);
    let proof = RoutesCleared::from_confirmed_cleanup(binding, Some(adapter));
    assert_eq!(slot.release(&proof), ReleaseState::ReferencesNotCleared);
    assert_eq!(mock.0.closes.get(), 0);
    assert_eq!(slot.stop_original_packets(), PacketStop::Closed);
    assert!(matches!(
        slot.start_packets(adapter, config, deadline, || true),
        Err(PacketError::Stopped)
    ));
    mock.0.present.set(Some(false));
    assert_eq!(slot.release(&proof), ReleaseState::Closed);
    assert_eq!((mock.0.ends.get(), mock.0.closes.get()), (2, 1));
}

#[test]
fn uncertain_end_never_repeats_terminal_or_closes_the_adapter() {
    let (binding, config, mock, mut slot, adapter, deadline) = packet_fixture();
    let key = slot
        .start_packets(adapter, config, deadline, || true)
        .unwrap();
    mock.0.end_panics.set(true);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| slot.stop_packets(&key)));
    assert!(result.is_err());
    assert_eq!(slot.stop_packets(&key), PacketStop::CleanupPending);
    assert_eq!(slot.stop_original_packets(), PacketStop::CleanupPending);
    let proof = RoutesCleared::from_confirmed_cleanup(binding, Some(adapter));
    assert_eq!(slot.release(&proof), ReleaseState::CleanupPending);
    assert_eq!((mock.0.ends.get(), mock.0.closes.get()), (1, 0));
}

#[test]
fn exact_original_stop_seals_competing_io_before_joining_the_held_owner_lock() {
    use crate::packet::OriginalAdmission;
    use std::sync::{Arc, Mutex, mpsc};
    let (binding, config, mock, mut slot, adapter, deadline) = packet_fixture();
    let admission = Arc::new(OriginalAdmission::new());
    assert_eq!(admission.seal(&binding), Ok(false));
    admission.bind(binding.clone());
    slot.packets
        .use_original_admission(admission.lookup(&binding).unwrap().unwrap());
    let key = slot
        .start_packets(adapter, config, deadline, || true)
        .unwrap();
    let mut wrong = binding.clone();
    wrong.underlay_epoch += 1;
    assert_eq!(admission.seal(&wrong), Err(PacketStop::ForeignSession));
    assert!(key.check_admission().is_ok());

    let hot_lock = Arc::new(Mutex::new(()));
    let native_work = hot_lock.lock().unwrap();
    let stopping_lock = hot_lock.clone();
    let (sealed, observe_seal) = mpsc::channel();
    let stopper = std::thread::spawn(move || {
        assert_eq!(admission.seal(&binding), Ok(true));
        sealed.send(()).unwrap();
        let _original = stopping_lock.lock().unwrap();
    });
    observe_seal.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(matches!(key.check_admission(), Err(PacketError::Revoked)));
    assert!(matches!(
        slot.send_packet(&key, &[1], || true),
        Err(PacketError::Revoked)
    ));
    assert_eq!(mock.0.ring.allocations.get(), 0);
    assert!(!stopper.is_finished());
    drop(native_work);
    stopper.join().unwrap();
    assert_eq!(slot.stop_original_packets(), PacketStop::Closed);
    assert_eq!(mock.0.ends.get(), 1);
}

#[derive(Default)]
struct AddressMock {
    rows: [Option<Readback>; 2],
    foreign: [bool; 2],
    create_attempts: Vec<(AddressSpec, u32)>,
    next_failure: Option<(usize, std::io::ErrorKind)>,
    foreign_after_create: Option<usize>,
    collide_on_create: Option<usize>,
    replace_first_readback: bool,
    foreign_v4_after_v6: bool,
}

impl AddressBackend for Mock {
    fn read_address(&self, spec: AddressSpec) -> std::io::Result<Readback> {
        assert_eq!(spec.adapter, id(ORIGINAL));
        Ok(
            self.0.address.borrow().rows[if spec.address.is_ipv6() { 1 } else { 0 }]
                .unwrap_or(Readback::Absent),
        )
    }

    fn foreign_address_exists(&self, spec: AddressSpec) -> std::io::Result<bool> {
        assert_eq!(spec.adapter, id(ORIGINAL));
        Ok(self.0.address.borrow().foreign[if spec.address.is_ipv6() { 1 } else { 0 }])
    }

    fn create_address(&self, spec: AddressSpec, valid_seconds: u32) -> CreateAddress {
        assert_eq!(spec.adapter, id(ORIGINAL));
        let family = if spec.address.is_ipv6() { 1 } else { 0 };
        let mut addresses = self.0.address.borrow_mut();
        addresses.create_attempts.push((spec, valid_seconds));
        if addresses.collide_on_create == Some(family) {
            return CreateAddress::Collision;
        }
        assert!(addresses.rows[family].is_none() && !addresses.foreign[family]);
        if addresses
            .next_failure
            .is_some_and(|(failed, _)| failed == family)
        {
            let (_, error) = addresses.next_failure.take().unwrap();
            return CreateAddress::Failed(error.into());
        }
        let stamp = addresses.create_attempts.len() as i64;
        addresses.rows[family] = Some(Readback::Exact {
            stamp,
            dad: Ok(AddressDad::Tentative),
            valid_seconds,
            preferred_seconds: valid_seconds,
            skip_as_source: spec.skip_as_source(),
        });
        if addresses.foreign_after_create == Some(family) {
            addresses.foreign[family] = true;
        }
        if addresses.replace_first_readback {
            addresses.rows[family] = Some(Readback::Other);
        }
        if family == 1 && addresses.foreign_v4_after_v6 {
            addresses.foreign[0] = true;
        }
        CreateAddress::Created
    }
}

fn address_fixture(
    dual: bool,
) -> (
    LeaseBinding,
    ClientConfiguration,
    AddressConsent,
    Mock,
    Slot<Mock>,
    AdapterIdentity,
) {
    let mut configuration = ClientConfiguration {
        network: ExitNetwork {
            mtu: 1280,
            ipv4: "100.64.0.2".parse().unwrap(),
            ipv6: None,
            dns: vec!["1.1.1.1".parse().unwrap()],
            dns_service: None,
        },
        access: ExitDestinationPolicy::InternetOnly,
        expires_at_unix_seconds: std::time::UNIX_EPOCH.elapsed().unwrap().as_secs() + 60,
        dns_policy: ClientDnsPolicy::ExitOnly,
    };
    if dual {
        configuration.network.ipv6 = Some("fdff:1234::2".parse().unwrap());
    }
    let mut binding = binding();
    binding.config_digest = configuration.digest().unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let approval =
        ProvisioningConsent::from_confirmed_local_provisioning(binding.clone(), deadline).unwrap();
    let mock = Mock::new();
    let mut owner = Slot::new(binding.clone(), mock.clone());
    let adapter = owner.provision(&binding, &approval, || true).unwrap();
    let consent = AddressConsent::from_confirmed_local_addresses(
        binding.clone(),
        adapter,
        &configuration,
        deadline,
    )
    .unwrap();
    (binding, configuration, consent, mock, owner, adapter)
}

fn change_dad(mock: &Mock, family: usize, next: Result<AddressDad, AddressDadFailure>) {
    let mut addresses = mock.0.address.borrow_mut();
    let Some(Readback::Exact { dad, .. }) = &mut addresses.rows[family] else {
        panic!("expected original row")
    };
    *dad = next;
}

#[test]
fn partial_dual_stack_retry_keeps_original_v4_and_distinguishes_dad_in_each_family() {
    let (binding, config, consent, mock, mut owner, _) = address_fixture(true);
    mock.0.address.borrow_mut().next_failure = Some((1, std::io::ErrorKind::PermissionDenied));
    assert!(
        matches!(owner.prepare_addresses(&binding, &config, &consent, || true),
        Err(AddressError::Native { address, .. }) if address.is_ipv6())
    );
    change_dad(&mock, 0, Ok(AddressDad::Preferred));
    let receipt = owner
        .prepare_addresses(&binding, &config, &consent, || true)
        .unwrap();
    assert_eq!(
        receipt,
        AddressPreparation {
            ipv4: AddressDad::Preferred,
            ipv6: Some(AddressDad::Tentative)
        }
    );
    assert!(!receipt.is_preferred());
    {
        let addresses = mock.0.address.borrow();
        assert_eq!(
            addresses
                .create_attempts
                .iter()
                .map(|(spec, _)| spec.prefix())
                .collect::<Vec<_>>(),
            [32, 128, 128]
        );
        assert!(
            addresses
                .create_attempts
                .iter()
                .all(|(_, lifetime)| (1..=60).contains(lifetime))
        );
    }
    change_dad(&mock, 1, Ok(AddressDad::Preferred));
    assert!(
        owner
            .prepare_addresses(&binding, &config, &consent, || true)
            .unwrap()
            .is_preferred()
    );
    assert_eq!(mock.0.address.borrow().create_attempts.len(), 3);
}

#[test]
fn existing_and_racing_collisions_are_neither_adopted_nor_overwritten() {
    let (binding, config, consent, mock, mut owner, _) = address_fixture(false);
    mock.0.address.borrow_mut().rows[0] = Some(Readback::Exact {
        stamp: 222,
        skip_as_source: true,
        dad: Ok(AddressDad::Preferred),
        valid_seconds: 20,
        preferred_seconds: 20,
    });
    assert!(matches!(
        owner.prepare_addresses(&binding, &config, &consent, || true),
        Err(AddressError::Collision(_))
    ));
    assert!(mock.0.address.borrow().create_attempts.is_empty());
    assert!(matches!(
        mock.0.address.borrow().rows[0],
        Some(Readback::Exact { stamp: 222, .. })
    ));

    let (binding, config, consent, mock, mut owner, _) = address_fixture(false);
    mock.0.address.borrow_mut().foreign[0] = true;
    assert!(matches!(
        owner.prepare_addresses(&binding, &config, &consent, || true),
        Err(AddressError::Collision(_))
    ));
    assert!(mock.0.address.borrow().create_attempts.is_empty());
    assert!(mock.0.address.borrow().foreign[0]);
    let (binding, config, consent, mock, mut owner, _) = address_fixture(false);
    mock.0.address.borrow_mut().collide_on_create = Some(0);
    assert!(matches!(
        owner.prepare_addresses(&binding, &config, &consent, || true),
        Err(AddressError::Collision(_))
    ));
    assert!(matches!(
        owner.prepare_addresses(&binding, &config, &consent, || true),
        Err(AddressError::Collision(_))
    ));
    assert_eq!(mock.0.address.borrow().create_attempts.len(), 1);
}

#[test]
fn dad_failure_and_foreign_address_after_create_never_report_prepared() {
    let (binding, config, consent, mock, mut owner, _) = address_fixture(false);
    mock.0.address.borrow_mut().foreign_after_create = Some(0);
    assert!(matches!(
        owner.prepare_addresses(&binding, &config, &consent, || true),
        Err(AddressError::Collision(_))
    ));
    assert_eq!(mock.0.address.borrow().create_attempts.len(), 1);
    let (binding, config, consent, mock, mut owner, _) = address_fixture(false);
    owner
        .prepare_addresses(&binding, &config, &consent, || true)
        .unwrap();
    change_dad(&mock, 0, Err(AddressDadFailure::Duplicate));
    assert!(matches!(
        owner.prepare_addresses(&binding, &config, &consent, || true),
        Err(AddressError::Dad {
            failure: AddressDadFailure::Duplicate,
            ..
        })
    ));
    assert_eq!(mock.0.address.borrow().create_attempts.len(), 1);
    assert!(mock.0.address.borrow().rows[0].is_some());
}

#[test]
fn replacement_or_original_guid_drift_cannot_reuse_address_receipt() {
    let (binding, config, consent, mock, mut owner, adapter) = address_fixture(false);
    owner
        .prepare_addresses(&binding, &config, &consent, || true)
        .unwrap();
    {
        let mut addresses = mock.0.address.borrow_mut();
        let Some(Readback::Exact { stamp, .. }) = &mut addresses.rows[0] else {
            panic!("original row missing")
        };
        *stamp += 1;
    }
    assert!(matches!(
        owner.prepare_addresses(&binding, &config, &consent, || true),
        Err(AddressError::UnexpectedReadback(_))
    ));
    assert_eq!(mock.0.address.borrow().create_attempts.len(), 1);
    let mut replacement = adapter;
    replacement.guid[0] ^= 1;
    mock.0.current_luid.set(Some(replacement));
    assert!(matches!(
        owner.prepare_addresses(&binding, &config, &consent, || true),
        Err(AddressError::AdapterUnavailable)
    ));
    assert_eq!(mock.0.address.borrow().create_attempts.len(), 1);
}

#[test]
fn revocation_after_first_create_keeps_the_exact_original_until_observed_removal() {
    let (binding, config, consent, mock, mut owner, adapter) = address_fixture(true);
    assert!(matches!(
        owner.prepare_addresses(&binding, &config, &consent, || false),
        Err(AddressError::Revoked)
    ));
    assert!(mock.0.address.borrow().create_attempts.is_empty());
    let mut foreign = binding.clone();
    foreign.underlay_epoch += 1;
    assert!(matches!(
        owner.prepare_addresses(&foreign, &config, &consent, || true),
        Err(AddressError::ForeignBinding)
    ));
    let mut changed = config.clone();
    changed.expires_at_unix_seconds += 1;
    assert!(matches!(
        owner.prepare_addresses(&binding, &changed, &consent, || true),
        Err(AddressError::ConfigMismatch)
    ));
    assert!(matches!(
        owner.prepare_addresses(&binding, &config, &consent, || mock
            .0
            .address
            .borrow()
            .create_attempts
            .is_empty()),
        Err(AddressError::Revoked)
    ));
    assert_eq!(mock.0.address.borrow().create_attempts.len(), 1);
    assert!(mock.0.address.borrow().rows[0].is_some() && mock.0.address.borrow().rows[1].is_none());
    assert_eq!(owner.stop_original_packets(), PacketStop::Closed);
    assert!(matches!(
        owner.prepare_addresses(&binding, &config, &consent, || true),
        Err(AddressError::Revoked)
    ));
    let cleared = RoutesCleared::from_confirmed_cleanup(binding, Some(adapter));
    assert_eq!(owner.release(&cleared), ReleaseState::CleanupPending);
    assert_eq!(mock.0.closes.get(), 1);
    mock.0.present.set(Some(false));
    assert_eq!(owner.release(&cleared), ReleaseState::Closed);
    assert_eq!(mock.0.closes.get(), 1);
}

#[test]
fn first_readback_contradiction_and_second_family_race_remain_unprepared() {
    let (binding, config, consent, mock, mut owner, _) = address_fixture(false);
    mock.0.address.borrow_mut().replace_first_readback = true;
    assert!(matches!(
        owner.prepare_addresses(&binding, &config, &consent, || true),
        Err(AddressError::UnexpectedReadback(_))
    ));
    mock.0.address.borrow_mut().rows[0] = Some(Readback::Exact {
        stamp: 327,
        skip_as_source: true,
        dad: Ok(AddressDad::Preferred),
        valid_seconds: 20,
        preferred_seconds: 20,
    });
    assert!(matches!(
        owner.prepare_addresses(&binding, &config, &consent, || true),
        Err(AddressError::UnexpectedReadback(_))
    ));
    assert_eq!(mock.0.address.borrow().create_attempts.len(), 1);

    let (binding, config, consent, mock, mut owner, _) = address_fixture(true);
    mock.0.address.borrow_mut().foreign_v4_after_v6 = true;
    assert!(
        matches!(owner.prepare_addresses(&binding, &config, &consent, || true),
        Err(AddressError::Collision(address)) if address.is_ipv4())
    );
    assert_eq!(mock.0.address.borrow().create_attempts.len(), 2);
    assert!(mock.0.address.borrow().foreign[0]);
}

#[test]
fn setup_retirement_requires_packet_end_and_verified_absence_before_receipt() {
    let (binding, configuration, mock, mut slot, adapter, deadline) = packet_fixture();
    let _session = slot
        .start_packets(adapter, configuration, deadline, || true)
        .unwrap();
    let mut foreign = binding.clone();
    foreign.underlay_epoch += 1;
    assert!(matches!(
        slot.retire_adapter_setup(&foreign),
        SetupRetirement::ForeignBinding
    ));
    assert!(matches!(
        slot.retire_adapter_setup(&binding),
        SetupRetirement::Pending
    ));
    assert_eq!(mock.0.closes.get(), 0);
    assert_eq!(slot.stop_original_packets(), PacketStop::Closed);
    assert!(matches!(
        slot.retire_adapter_setup(&binding),
        SetupRetirement::Pending
    ));
    assert_eq!(mock.0.closes.get(), 1);
    mock.0.present.set(Some(false));
    for _ in 0..2 {
        let SetupRetirement::Verified(proof) = slot.retire_adapter_setup(&binding) else {
            panic!("original absence was not verified");
        };
        assert_eq!(proof.binding(), &binding);
        assert_eq!(proof.published_adapter(), Some(adapter));
        assert_eq!(
            proof.observed_interfaces_absent().collect::<Vec<_>>(),
            [adapter]
        );
    }
    assert_eq!((mock.0.ends.get(), mock.0.closes.get()), (1, 1));
}

#[test]
fn setup_retirement_seals_before_start_but_preserves_initialization_uncertainty() {
    let binding = binding();
    let mut parked: Parking<Mock> = Parking::Empty;
    let SetupRetirement::Verified(proof) = parked.retire_adapter_setup(&binding) else {
        panic!("empty original should seal");
    };
    assert_eq!(proof.binding(), &binding);
    assert_eq!(proof.published_adapter(), None);
    assert!(proof.observed_interfaces_absent().next().is_none());
    assert_eq!(parked.begin(&binding), Err(AdapterRetention::Closed));
    let mut foreign = binding.clone();
    foreign.underlay_epoch += 1;
    assert!(matches!(
        parked.retire_adapter_setup(&foreign),
        SetupRetirement::ForeignBinding
    ));

    let mut initializing: Parking<Mock> = Parking::Empty;
    initializing.begin(&binding).unwrap();
    assert!(matches!(
        initializing.retire_adapter_setup(&binding),
        SetupRetirement::Pending
    ));
    initializing.fail(&binding);
    assert!(matches!(
        initializing.retire_adapter_setup(&binding),
        SetupRetirement::Pending
    ));
}

#[test]
fn source_address_requires_fresh_original_and_checks_dad_for_both_families() {
    let (binding, config, isolated, mock, mut owner, _) = address_fixture(false);
    let source = ActivationConsent::for_test(isolated);
    let isolated = AddressConsent::from_confirmed_local_addresses(
        binding.clone(),
        owner.published.unwrap(),
        &config,
        Instant::now() + Duration::from_secs(30),
    )
    .unwrap();
    owner
        .prepare_addresses(&binding, &config, &isolated, || true)
        .unwrap();
    assert!(matches!(
        owner.prepare_source_addresses(&binding, &config, &source, |_| true),
        Err(AddressError::RetireOriginal)
    ));
    assert_eq!(mock.0.address.borrow().create_attempts.len(), 1);
    assert!(
        mock.0.address.borrow().create_attempts[0]
            .0
            .skip_as_source()
    );

    let (binding, config, isolated, mock, mut owner, _) = address_fixture(true);
    let source = ActivationConsent::for_test(isolated);
    assert!(
        !owner
            .prepare_source_addresses(&binding, &config, &source, |_| true)
            .unwrap()
            .is_preferred()
    );
    change_dad(&mock, 0, Ok(AddressDad::Preferred));
    assert!(
        !owner
            .prepare_source_addresses(&binding, &config, &source, |_| true)
            .unwrap()
            .is_preferred()
    );
    change_dad(&mock, 1, Ok(AddressDad::Preferred));
    assert!(
        owner
            .prepare_source_addresses(&binding, &config, &source, |_| true)
            .unwrap()
            .is_preferred()
    );
    let state = mock.0.address.borrow();
    assert_eq!(state.create_attempts.len(), 2);
    assert!(
        state
            .create_attempts
            .iter()
            .all(|(spec, _)| !spec.skip_as_source())
    );
}

#[test]
fn source_address_partial_create_and_replaced_stamp_require_original_retirement() {
    let (binding, config, isolated, mock, mut owner, adapter) = address_fixture(true);
    let source = ActivationConsent::for_test(isolated);
    mock.0.address.borrow_mut().next_failure = Some((1, io::ErrorKind::PermissionDenied));
    assert!(
        matches!(owner.prepare_source_addresses(&binding, &config, &source, |_| true),
        Err(AddressError::Native { address, .. }) if address.is_ipv6())
    );
    assert!(matches!(
        owner.prepare_source_addresses(&binding, &config, &source, |_| true),
        Err(AddressError::RetireOriginal)
    ));
    assert_eq!(mock.0.address.borrow().create_attempts.len(), 2);
    assert!(matches!(
        owner.retire_adapter_setup(&binding),
        SetupRetirement::Pending
    ));
    assert_eq!(mock.0.closes.get(), 0);
    let cleared = RoutesCleared::from_confirmed_cleanup(binding, Some(adapter));
    assert_eq!(owner.release(&cleared), ReleaseState::CleanupPending);
    mock.0.present.set(Some(false));
    assert_eq!(owner.release(&cleared), ReleaseState::Closed);
    assert_eq!(mock.0.closes.get(), 1);

    let (binding, config, isolated, mock, mut owner, _) = address_fixture(false);
    let source = ActivationConsent::for_test(isolated);
    owner
        .prepare_source_addresses(&binding, &config, &source, |_| true)
        .unwrap();
    {
        let mut addresses = mock.0.address.borrow_mut();
        let Some(Readback::Exact { stamp, .. }) = &mut addresses.rows[0] else {
            panic!("missing row")
        };
        *stamp += 1;
    }
    assert!(
        matches!(owner.prepare_source_addresses(&binding, &config, &source, |_| true),
        Err(AddressError::UnexpectedReadback(address)) if address.is_ipv4())
    );
    assert!(matches!(
        owner.prepare_source_addresses(&binding, &config, &source, |_| true),
        Err(AddressError::RetireOriginal)
    ));
    assert_eq!(mock.0.address.borrow().create_attempts.len(), 1);
}

#[test]
fn source_address_gate_loss_never_creates_or_retries_after_uncertain_effects() {
    let (binding, config, isolated, mock, mut owner, _) = address_fixture(true);
    let consent = ActivationConsent::for_test(isolated);
    assert!(matches!(
        owner.prepare_source_addresses(&binding, &config, &consent, |_| false),
        Err(AddressError::Revoked)
    ));
    assert!(mock.0.address.borrow().create_attempts.is_empty());

    assert!(matches!(
        owner.prepare_source_addresses(&binding, &config, &consent, |_| mock
            .0
            .address
            .borrow()
            .create_attempts
            .is_empty()),
        Err(AddressError::Revoked)
    ));
    assert_eq!(mock.0.address.borrow().create_attempts.len(), 1);
    assert!(matches!(
        owner.prepare_source_addresses(&binding, &config, &consent, |_| true),
        Err(AddressError::RetireOriginal)
    ));
    assert_eq!(mock.0.address.borrow().create_attempts.len(), 1);
}

struct RouteMock {
    rows: Vec<Ipv4DefaultRow>,
    attempts: usize,
    lost_reply: bool,
    selected_foreign: bool,
    foreign_sample: Option<Ipv4Addr>,
    original_metric: Ipv4InterfaceMetric,
    foreign_metric: u32,
    metric_writes: usize,
    uncertain_metric_write: bool,
    selected_samples: Vec<Ipv4Addr>,
    inside_native_edge: bool,
}

impl Default for RouteMock {
    fn default() -> Self {
        Self {
            rows: vec![],
            attempts: 0,
            lost_reply: false,
            selected_foreign: false,
            foreign_sample: None,
            original_metric: Ipv4InterfaceMetric {
                automatic: true,
                value: 10,
            },
            foreign_metric: 20,
            metric_writes: 0,
            uncertain_metric_write: false,
            selected_samples: vec![],
            inside_native_edge: false,
        }
    }
}

fn default_row(luid: u64) -> Ipv4DefaultRow {
    Ipv4DefaultRow {
        luid: NonZeroU64::new(luid).unwrap(),
        interface_index: luid as u32,
        next_hop: Ipv4Addr::UNSPECIFIED,
        metric: 1,
        protocol: 3,
        valid_lifetime: 30,
        preferred_lifetime: 30,
    }
}

use std::{net::Ipv4Addr, sync::atomic::AtomicBool};

impl RouteBackend for Mock {
    fn original_ipv4_metric(&self, adapter: AdapterIdentity) -> io::Result<Ipv4InterfaceMetric> {
        assert_eq!(adapter, id(ORIGINAL));
        Ok(self.0.route.borrow().original_metric)
    }

    fn foreign_default_metric(&self, row: Ipv4DefaultRow) -> io::Result<u32> {
        assert_ne!(row.luid.get(), ORIGINAL);
        Ok(self.0.route.borrow().foreign_metric)
    }

    fn set_original_ipv4_metric(
        &self,
        adapter: AdapterIdentity,
        before: Ipv4InterfaceMetric,
        manual: u32,
        current: &impl Fn() -> bool,
    ) -> io::Result<()> {
        self.0.route.borrow_mut().inside_native_edge = true;
        let live = current();
        self.0.route.borrow_mut().inside_native_edge = false;
        if !live {
            return Err(io::ErrorKind::Interrupted.into());
        }
        assert_eq!(adapter, id(ORIGINAL));
        let mut route = self.0.route.borrow_mut();
        assert_eq!(route.original_metric, before);
        route.metric_writes += 1;
        route.original_metric = Ipv4InterfaceMetric {
            automatic: false,
            value: manual,
        };
        if route.uncertain_metric_write {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(())
    }

    fn ipv4_default_rows(&self) -> io::Result<Vec<Ipv4DefaultRow>> {
        Ok(self.0.route.borrow().rows.clone())
    }

    fn create_ipv4_default(
        &self,
        spec: Ipv4DefaultSpec,
        current: &impl Fn() -> Option<u32>,
    ) -> CreateDefault {
        self.0.route.borrow_mut().inside_native_edge = true;
        let lifetime = current();
        self.0.route.borrow_mut().inside_native_edge = false;
        let Some(valid_lifetime) = lifetime else {
            return CreateDefault::Uncertain(io::ErrorKind::Interrupted.into());
        };
        let mut route = self.0.route.borrow_mut();
        route.attempts += 1;
        if route
            .rows
            .iter()
            .any(|row| row.luid == spec.adapter.interface_luid())
        {
            return CreateDefault::Duplicate;
        }
        let mut row = default_row(ORIGINAL);
        row.metric = spec.metric;
        row.valid_lifetime = valid_lifetime;
        row.preferred_lifetime = valid_lifetime;
        route.rows.push(row);
        if route.lost_reply {
            CreateDefault::Uncertain(io::ErrorKind::TimedOut.into())
        } else {
            CreateDefault::Created
        }
    }

    fn observe_ipv4_default(&self, spec: Ipv4DefaultSpec) -> io::Result<EffectiveIpv4Default> {
        let mut route = self.0.route.borrow_mut();
        route.selected_samples.push(spec.sample);
        let foreign = route.selected_foreign || route.foreign_sample == Some(spec.sample);
        let row = route
            .rows
            .iter()
            .find(|row| (row.luid == spec.adapter.interface_luid()) != foreign)
            .copied()
            .ok_or(io::ErrorKind::NotFound)?;
        let interface_metric = if foreign {
            route.foreign_metric
        } else {
            route.original_metric.value
        };
        Ok(EffectiveIpv4Default {
            row,
            source: spec.source,
            interface_metric,
        })
    }
}

#[test]
fn ipv4_default_requires_owned_preferred_source_and_effective_selection() {
    let (binding, config, address, mock, mut owner, adapter) = address_fixture(false);
    let deadline = Instant::now() + Duration::from_secs(20);
    let session = owner
        .start_packets(adapter, config.clone(), deadline, || true)
        .unwrap();
    let source = ActivationConsent::for_test(address);
    let revoked = AtomicBool::new(false);
    let consent = DefaultRouteConsent::for_test(
        &binding,
        &session,
        adapter,
        "8.8.8.8".parse().unwrap(),
        deadline,
        &revoked,
    );
    assert!(matches!(
        owner.prepare_ipv4_default(&binding, &config, &consent, |_| true),
        Err(DefaultRouteError::SourceUnavailable)
    ));
    owner
        .prepare_source_addresses(&binding, &config, &source, |_| true)
        .unwrap();
    assert!(matches!(
        owner.prepare_ipv4_default(&binding, &config, &consent, |_| true),
        Err(DefaultRouteError::SourceUnavailable)
    ));
    change_dad(&mock, 0, Ok(AddressDad::Preferred));
    assert!(matches!(
        owner.prepare_ipv4_default(&binding, &config, &consent, |_| false),
        Err(DefaultRouteError::SourceUnavailable)
    ));
    mock.0.route.borrow_mut().rows.push(default_row(75));
    owner
        .prepare_ipv4_default(&binding, &config, &consent, |_| true)
        .unwrap();
    mock.0.route.borrow_mut().rows[0] = default_row(76);
    owner
        .prepare_ipv4_default(&binding, &config, &consent, |_| true)
        .unwrap();
    mock.0.route.borrow_mut().selected_foreign = true;
    assert!(matches!(
        owner.prepare_ipv4_default(&binding, &config, &consent, |_| true),
        Err(DefaultRouteError::Superseded)
    ));
    assert!(matches!(
        owner.prepare_ipv4_default(&binding, &config, &consent, |_| true),
        Err(DefaultRouteError::RetirementRequired)
    ));
    assert_eq!(mock.0.route.borrow().attempts, 1);
}

#[test]
fn ipv4_default_preexisting_and_lost_create_have_distinct_debt_and_absence() {
    let (binding, config, address, mock, mut owner, adapter) = address_fixture(false);
    let deadline = Instant::now() + Duration::from_secs(20);
    let session = owner
        .start_packets(adapter, config.clone(), deadline, || true)
        .unwrap();
    owner
        .prepare_source_addresses(
            &binding,
            &config,
            &ActivationConsent::for_test(address),
            |_| true,
        )
        .unwrap();
    change_dad(&mock, 0, Ok(AddressDad::Preferred));
    let revoked = AtomicBool::new(false);
    let consent = DefaultRouteConsent::for_test(
        &binding,
        &session,
        adapter,
        "8.8.8.8".parse().unwrap(),
        deadline,
        &revoked,
    );
    mock.0.route.borrow_mut().rows.push(default_row(ORIGINAL));
    assert!(matches!(
        owner.prepare_ipv4_default(&binding, &config, &consent, |_| true),
        Err(DefaultRouteError::ExistingRoute)
    ));
    assert_eq!(mock.0.route.borrow().attempts, 0);
    assert_eq!(
        owner.retire_ipv4_default(&binding),
        Ipv4DefaultRetirement::NeverEntered
    );
    {
        let mut route = mock.0.route.borrow_mut();
        route.rows.clear();
        route.lost_reply = true;
    }
    assert!(
        matches!(owner.prepare_ipv4_default(&binding, &config, &consent, |_| true),
        Err(DefaultRouteError::Native(error)) if error.kind() == io::ErrorKind::TimedOut)
    );
    assert!(matches!(
        owner.prepare_ipv4_default(&binding, &config, &consent, |_| true),
        Err(DefaultRouteError::RetirementRequired)
    ));
    assert_eq!(
        owner.retire_ipv4_default(&binding),
        Ipv4DefaultRetirement::Pending
    );
    assert_eq!(owner.stop_original_packets(), PacketStop::Closed);
    assert!(matches!(
        owner.retire_source_preparation(&binding),
        SourcePreparationRetirement::Pending
    ));
    assert!(matches!(
        owner.retire_adapter_setup(&binding),
        SetupRetirement::Pending
    ));
    assert_eq!(
        owner.release(&RoutesCleared::from_confirmed_cleanup(
            binding.clone(),
            Some(adapter)
        )),
        ReleaseState::ReferencesNotCleared
    );
    mock.0.present.set(Some(false));
    assert_eq!(
        owner.retire_ipv4_default(&binding),
        Ipv4DefaultRetirement::Pending
    );
    assert_eq!(mock.0.closes.get(), 1);
    mock.0.route.borrow_mut().rows = vec![default_row(75)];
    assert!(matches!(
        owner.retire_ipv4_default(&binding),
        Ipv4DefaultRetirement::Verified(_)
    ));
    assert_eq!(mock.0.route.borrow().rows, [default_row(75)]);
    assert_eq!(mock.0.route.borrow().attempts, 1);
}

#[test]
fn ipv4_default_metric_preserves_viable_settings_and_rechecks_each_resolver() {
    for (foreign_metric, writes) in [(20, 0), (2, 1), (9, 1)] {
        let (binding, config, address, mock, mut owner, adapter) = address_fixture(false);
        let deadline = Instant::now() + Duration::from_secs(20);
        let session = owner
            .start_packets(adapter, config.clone(), deadline, || true)
            .unwrap();
        owner
            .prepare_source_addresses(
                &binding,
                &config,
                &ActivationConsent::for_test(address),
                |_| true,
            )
            .unwrap();
        change_dad(&mock, 0, Ok(AddressDad::Preferred));
        let revoked = AtomicBool::new(false);
        let sample = Ipv4Addr::new(8, 8, 8, 8);
        let consent =
            DefaultRouteConsent::for_test(&binding, &session, adapter, sample, deadline, &revoked);
        {
            let mut route = mock.0.route.borrow_mut();
            route.foreign_metric = foreign_metric;
            route.rows.push(default_row(75));
        }
        let result = owner
            .prepare_ipv4_default(&binding, &config, &consent, |_| true)
            .unwrap();
        {
            let mut route = mock.0.route.borrow_mut();
            assert_eq!(route.metric_writes, writes);
            assert_eq!(route.original_metric.automatic, writes == 0);
            assert_eq!(route.rows[0], default_row(75));
            assert_eq!(result.row.metric, 0);
            assert_eq!(result.interface_metric, if writes == 0 { 10 } else { 1 });
            for resolver in &config.network.dns {
                let std::net::IpAddr::V4(resolver) = resolver else {
                    unreachable!()
                };
                assert!(route.selected_samples.contains(resolver));
                route.foreign_sample = Some(*resolver);
            }
        }
        assert!(matches!(
            owner.prepare_ipv4_default(&binding, &config, &consent, |_| true),
            Err(DefaultRouteError::Superseded)
        ));
        assert_eq!(mock.0.route.borrow().attempts, 1);
    }
}

#[test]
fn ipv4_default_metric_tie_stop_and_uncertain_write_keep_the_original_owner() {
    use std::sync::atomic::Ordering;

    for (foreign_metric, uncertain, stop_after_metric) in
        [(0, false, false), (2, true, false), (2, false, true)]
    {
        let (binding, config, address, mock, mut owner, adapter) = address_fixture(false);
        let deadline = Instant::now() + Duration::from_secs(20);
        let session = owner
            .start_packets(adapter, config.clone(), deadline, || true)
            .unwrap();
        owner
            .prepare_source_addresses(
                &binding,
                &config,
                &ActivationConsent::for_test(address),
                |_| true,
            )
            .unwrap();
        change_dad(&mock, 0, Ok(AddressDad::Preferred));
        let revoked = AtomicBool::new(false);
        let consent = DefaultRouteConsent::for_test(
            &binding,
            &session,
            adapter,
            Ipv4Addr::new(8, 8, 8, 8),
            deadline,
            &revoked,
        );
        {
            let mut route = mock.0.route.borrow_mut();
            route.rows.push(default_row(75));
            route.foreign_metric = foreign_metric;
            route.uncertain_metric_write = uncertain;
        }
        let result = owner.prepare_ipv4_default(&binding, &config, &consent, |_| {
            if stop_after_metric && mock.0.route.borrow().metric_writes != 0 {
                revoked.store(true, Ordering::Release);
            }
            true
        });
        if uncertain {
            assert!(
                matches!(result, Err(DefaultRouteError::Native(error)) if error.kind() == io::ErrorKind::TimedOut)
            );
        } else if stop_after_metric {
            assert!(matches!(result, Err(DefaultRouteError::Revoked)));
        } else {
            assert!(matches!(result, Err(DefaultRouteError::Superseded)));
        }
        assert_eq!(mock.0.route.borrow().attempts, 0);
        assert_eq!(mock.0.route.borrow().rows, [default_row(75)]);
        assert_eq!(
            mock.0.route.borrow().metric_writes,
            (foreign_metric != 0) as usize
        );
        if foreign_metric == 0 {
            assert_eq!(
                owner.retire_ipv4_default(&binding),
                Ipv4DefaultRetirement::NeverEntered
            );
        } else {
            assert!(matches!(
                owner.retire_source_preparation(&binding),
                SourcePreparationRetirement::Pending
            ));
            assert_eq!(owner.stop_original_packets(), PacketStop::Closed);
            mock.0.present.set(Some(false));
            assert!(matches!(
                owner.retire_ipv4_default(&binding),
                Ipv4DefaultRetirement::Verified(_)
            ));
        }
    }
}

#[test]
fn suspended_packet_session_seals_all_key_copies_without_ending_native_rings() {
    let (binding, configuration, mock, mut slot, adapter, deadline) = packet_fixture();
    let session = slot
        .start_packets(adapter, configuration, deadline, || true)
        .unwrap();
    let copy = session.clone();
    let (_, foreign_config, _, mut foreign_slot, foreign_adapter, foreign_deadline) =
        packet_fixture();
    let foreign = foreign_slot
        .start_packets(foreign_adapter, foreign_config, foreign_deadline, || true)
        .unwrap();
    assert!(!foreign_slot.seal_retained_packet_session(Some(&copy)));
    assert!(foreign.check_admission().is_ok());
    assert!(slot.seal_retained_packet_session(Some(&session)));
    assert!(slot.packet_session_retained_and_sealed(&copy));
    assert!(matches!(
        slot.send_packet(&copy, &[], || true),
        Err(PacketError::Revoked)
    ));
    assert_eq!(mock.0.ends.get(), 0);
    assert!(matches!(
        slot.retire_adapter_setup(&binding),
        SetupRetirement::Pending
    ));
    assert_eq!(mock.0.closes.get(), 0);
    assert_eq!(slot.stop_original_packets(), PacketStop::Closed);
    assert!(!slot.packet_session_retained_and_sealed(&session));
    assert_eq!(mock.0.ends.get(), 1);
}

#[test]
fn ipv4_default_revalidates_original_authority_inside_both_native_write_gates() {
    for foreign_metric in [2, 20] {
        let (binding, config, address, mock, mut owner, adapter) = address_fixture(false);
        let deadline = Instant::now() + Duration::from_secs(20);
        let session = owner
            .start_packets(adapter, config.clone(), deadline, || true)
            .unwrap();
        owner
            .prepare_source_addresses(
                &binding,
                &config,
                &ActivationConsent::for_test(address),
                |_| true,
            )
            .unwrap();
        change_dad(&mock, 0, Ok(AddressDad::Preferred));
        let revoked = AtomicBool::new(false);
        let current = || !mock.0.route.borrow().inside_native_edge;
        let mut consent = DefaultRouteConsent::for_test(
            &binding,
            &session,
            adapter,
            Ipv4Addr::new(8, 8, 8, 8),
            deadline,
            &revoked,
        );
        consent.read_original = &current;
        mock.0.route.borrow_mut().foreign_metric = foreign_metric;
        mock.0.route.borrow_mut().rows.push(default_row(75));
        assert!(
            matches!(owner.prepare_ipv4_default(&binding, &config, &consent, |_| true),
            Err(DefaultRouteError::Native(error)) if error.kind() == io::ErrorKind::Interrupted)
        );
        let state = mock.0.route.borrow();
        assert_eq!((state.metric_writes, state.attempts), (0, 0));
        assert_eq!(state.rows, [default_row(75)]);
    }
}
